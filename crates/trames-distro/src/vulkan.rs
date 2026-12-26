// SPDX-License-Identifier: GPL-3.0-or-later
//! Install app-owned graphics/video libraries before guest startup.
use crate::{Errno, Error, Vfs, AT_FDCWD};
use std::{
    io::Read,
    sync::atomic::{AtomicU64, Ordering},
};
static NEXT_STAGING: AtomicU64 = AtomicU64::new(1);
const LIMIT: usize = 4 * 1024 * 1024;
const GALLIUM_LIMIT: usize = 64 * 1024 * 1024;
/// Only prepend this path while the guest graphics accelerator is enabled.
/// The distro's normal EGL and Gallium remain usable when acceleration is off.
pub const ZINK_LIBRARY_PATH: &str = "/usr/local/lib/trames/graphics";
const ZINK_EGL: &[u8] = b"/usr/local/lib/trames/graphics/libEGL.so.1";
const ZINK_VENDOR: &[u8] = b"/usr/local/lib/trames/graphics/libEGL_mesa.so.0";
pub const ZINK_VENDOR_MANIFEST: &str = "/usr/local/lib/trames/graphics/50_mesa.json";
const ZINK_VENDOR_JSON: &[u8] =
    br#"{"file_format_version":"1.0.0","ICD":{"library_path":"libEGL_mesa.so.0"}}"#;
const ZINK_GALLIUM: &[u8] = b"/usr/local/lib/trames/graphics/libgallium-25.1.9.so";
const LIBRARY: &[u8] = b"/usr/lib/libtrames_vulkan_icd.so";
const MANIFEST: &[u8] = b"/usr/share/vulkan/icd.d/trames.json";
const JSON: &[u8] = br#"{"file_format_version":"1.0.0","ICD":{"api_version":"1.1.0","library_path":"/usr/lib/libtrames_vulkan_icd.so"}}"#;
pub(crate) const ALSA_PLUGIN_MUSL: &[u8] = b"/usr/lib/alsa-lib/libasound_module_pcm_trames.so";
#[cfg(not(feature = "guest-amd64"))]
pub(crate) const ALSA_PLUGIN_GLIBC: &[u8] =
    b"/usr/lib/aarch64-linux-gnu/alsa-lib/libasound_module_pcm_trames.so";
#[cfg(feature = "guest-amd64")]
pub(crate) const ALSA_PLUGIN_GLIBC: &[u8] =
    b"/usr/lib/x86_64-linux-gnu/alsa-lib/libasound_module_pcm_trames.so";
const ALSA_CONF: &[u8] = b"/etc/asound.conf";
// Omit </usr/share/alsa/alsa.conf> because standard ALSA already loads /etc/asound.conf.
const ALSA_SYSTEM_CONF: &[u8] = b"# Expose the Trames native PCM plugin as the default ALSA device.\npcm.trames {\n    type trames\n    hint { show on description \"Trames host audio\" }\n}\npcm.!default {\n    type plug\n    slave.pcm trames\n    hint { show on description \"Trames host audio\" }\n}\n";

/// Prepare `<ISA>/<glibc|musl>/libtrames_vulkan_icd.so` before named guest startup.
/// Missing bundle entries may reuse the installed ICD through the same validator.
pub fn prepare_vulkan_icd(bundle: &std::path::Path, vfs: &mut Vfs) -> Result<bool, Error> {
    crate::guest_assets::prepare(
        bundle,
        vfs,
        "libtrames_vulkan_icd.so",
        [LIBRARY, LIBRARY],
        "Vulkan ICD",
        |reader, vfs, _| install_vulkan_icd(reader, vfs),
    )
}

/// Optionally install the paired, app-owned Mesa libraries. Returns whether a
/// complete pair is available, not whether its files changed. Incomplete pairs
/// fail cold startup before any guest can load Mesa's private frontend ABI.
pub fn prepare_zink(bundle: &std::path::Path, vfs: &mut Vfs) -> Result<bool, Error> {
    use crate::guest_assets::{exists, BUNDLE_ARCH, GLIBC_LOADER};
    let libc = match (exists(vfs, GLIBC_LOADER)?, exists(vfs, crate::MUSL_LOADER)?) {
        (true, false) => "glibc",
        (false, true) => "musl",
        _ => {
            return Err(Error::Invalid(
                "guest Mesa requires an unambiguous guest loader",
            ));
        }
    };
    let source = bundle.join(BUNDLE_ARCH).join(libc);
    let bundled = (
        source.join("libEGL.so.1").try_exists()?,
        source.join("libgallium-25.1.9.so").try_exists()?,
    );
    // Debian libGL uses GLVND. Its EGL loader and Mesa vendor must use the
    // same dispatch table. The standalone musl EGL has no vendor library.
    let vendor = source.join("libEGL_mesa.so.0").try_exists()?;
    if vendor && (!bundled.0 || libc != "glibc") {
        return Err(Error::Invalid(
            "unexpected Mesa EGL vendor without glibc loader",
        ));
    }
    if bundled.0 != bundled.1 {
        return Err(Error::Invalid(
            "guest Mesa bundle requires paired EGL and Gallium",
        ));
    }
    if !bundled.0 {
        match (exists(vfs, ZINK_EGL)?, exists(vfs, ZINK_GALLIUM)?) {
            (false, false) => return Ok(false),
            (true, true) => (),
            _ => return Err(Error::Invalid("installed guest Mesa pair is incomplete")),
        }
    }
    let glvnd = vendor
        || (!bundled.0
            && libc == "glibc"
            && (exists(vfs, ZINK_VENDOR)? || exists(vfs, ZINK_VENDOR_MANIFEST.as_bytes())?));
    let mut libraries = vec![("libgallium-25.1.9.so", ZINK_GALLIUM, GALLIUM_LIMIT)];
    if glvnd {
        libraries.push(("libEGL_mesa.so.0", ZINK_VENDOR, LIMIT));
    }
    libraries.push(("libEGL.so.1", ZINK_EGL, LIMIT));
    for (name, path, limit) in libraries {
        crate::guest_assets::prepare_with_limit(
            bundle,
            vfs,
            name,
            [path, path],
            "Mesa EGL/Zink",
            limit,
            |reader, vfs, _| install_library(reader, vfs, path, limit),
        )?;
    }
    if glvnd {
        replace(vfs, ZINK_VENDOR_MANIFEST.as_bytes(), ZINK_VENDOR_JSON)?;
    }
    Ok(true)
}

/// Validate before changing the namespace, keep identical inodes, and replace
/// updated files with a synced sibling + atomic rename before guest startup.
pub fn install_vulkan_icd(reader: &mut impl Read, vfs: &mut Vfs) -> Result<bool, Error> {
    use trames_elf::GuestAbi;
    let library =
        install_library_for::<{ crate::SelectedAbi::ELF_MACHINE }>(reader, vfs, LIBRARY, LIMIT)?;
    let manifest = replace(vfs, MANIFEST, JSON)?;
    Ok(library || manifest)
}
/// The optional app-owned Mesa EGL platform adapter uses the standard SONAME
/// in musl's /usr/local/lib search path. Original apk-owned Mesa/Gallium files
/// stay under /usr/lib, so installing/upgrading signed packages cannot overwrite
/// the adapter and existing rootfs data needs no migration.
pub fn install_zink_egl(reader: &mut impl Read, vfs: &mut Vfs) -> Result<bool, Error> {
    install_library(reader, vfs, b"/usr/local/lib/libEGL.so.1", LIMIT)
}
/// The EGL frontend and Gallium share Mesa's private ABI. Install the matching
/// patched Zink library beside EGL, leaving signed distro package files intact.
pub fn install_zink_gallium(reader: &mut impl Read, vfs: &mut Vfs) -> Result<bool, Error> {
    install_library(
        reader,
        vfs,
        b"/usr/local/lib/libgallium-25.1.9.so",
        GALLIUM_LIMIT,
    )
}
/// Publish the app-owned driver only after successful VA setup. Firefox's RDD
/// broker can open libraries in the graphics loader path. LIBVA_DRIVERS_PATH
/// alone selects the file but does not make its directory visible to RDD.
pub fn add_vaapi_environment(env: &mut Vec<String>) {
    const DRI: &str = "/usr/local/lib/dri";
    if let Some(path) = env
        .iter_mut()
        .find(|item| item.starts_with("LD_LIBRARY_PATH="))
    {
        let mut dirs = path["LD_LIBRARY_PATH=".len()..].split(':');
        if dirs.clone().any(|p| p == ZINK_LIBRARY_PATH) && !dirs.any(|p| p == DRI) {
            path.push(':');
            path.push_str(DRI);
        }
    }
    env.extend([
        "LIBVA_DRIVER_NAME=trames".into(),
        format!("LIBVA_DRIVERS_PATH={DRI}"),
    ]);
}

/// A disabled grant neither probes the host GPU nor changes the guest.
pub fn prepare_vaapi(
    bundle: &std::path::Path,
    vfs: &mut Vfs,
    setting: &crate::environment::Switch,
) -> crate::environment::Result<bool> {
    use crate::guest_assets::{exists, BUNDLE_ARCH, GLIBC_LOADER};
    const DRIVER: &str = "trames_drv_video.so";
    const INSTALLED: &[u8] = b"/usr/local/lib/dri/trames_drv_video.so";
    if !setting.resolve(true)? {
        return Ok(false);
    }
    let libc = match (exists(vfs, GLIBC_LOADER)?, exists(vfs, crate::MUSL_LOADER)?) {
        (true, false) => "glibc",
        (false, true) => "musl",
        _ => return setting.resolve(false),
    };
    let available =
        bundle.join(BUNDLE_ARCH).join(libc).join(DRIVER).is_file() || exists(vfs, INSTALLED)?;
    if !setting.resolve(available && trames_video::capabilities() & 7 != 0)? {
        return Ok(false);
    }
    crate::guest_assets::prepare(
        bundle,
        vfs,
        DRIVER,
        [INSTALLED; 2],
        "VA-API driver",
        |reader, vfs, _| install_vaapi_driver(reader, vfs),
    )?;
    Ok(true)
}

/// Cold-start app-owned VA-API driver, using the same atomic
/// replacement and unchanged-file handling as the graphics adapters.
pub fn install_vaapi_driver(reader: &mut impl Read, vfs: &mut Vfs) -> Result<bool, Error> {
    install_library(
        reader,
        vfs,
        b"/usr/local/lib/dri/trames_drv_video.so",
        LIMIT,
    )
}
/// ABI-compatible decoder overlay; distro libraries remain under /usr/lib.
pub fn install_video_codec(
    reader: &mut impl Read,
    vfs: &mut Vfs,
    name: &str,
) -> Result<bool, Error> {
    if !matches!(
        name,
        "libavcodec.so.61" | "libavutil.so.59" | "libswresample.so.5" | "libswscale.so.8"
    ) {
        return Err(Error::Invalid("unsupported bundled video library"));
    }
    install_library(
        reader,
        vfs,
        format!("/usr/local/lib/{name}").as_bytes(),
        GALLIUM_LIMIT,
    )
}
/// Install the bundled ALSA PCM ioplug module and seed `/etc/asound.conf` if missing.
pub fn install_alsa_plugin(
    reader: &mut impl Read,
    vfs: &mut Vfs,
    glibc: bool,
) -> Result<bool, Error> {
    let plugin_path = if glibc {
        ALSA_PLUGIN_GLIBC
    } else {
        ALSA_PLUGIN_MUSL
    };
    use trames_elf::GuestAbi;
    let plugin = install_library_for::<{ crate::SelectedAbi::ELF_MACHINE }>(
        reader,
        vfs,
        plugin_path,
        LIMIT,
    )?;
    let conf = match vfs.stat_at(AT_FDCWD, ALSA_CONF) {
        Ok(_) => false,
        Err(Errno(2)) => replace(vfs, ALSA_CONF, ALSA_SYSTEM_CONF)?,
        Err(error) => return Err(Error::Vfs(error)),
    };
    Ok(plugin || conf)
}
pub(crate) fn install_library(
    reader: &mut impl Read,
    vfs: &mut Vfs,
    path: &[u8],
    limit: usize,
) -> Result<bool, Error> {
    use trames_elf::GuestAbi;
    install_library_for::<{ crate::SelectedAbi::ELF_MACHINE }>(reader, vfs, path, limit)
}
fn install_library_for<const MACHINE: u16>(
    reader: &mut impl Read,
    vfs: &mut Vfs,
    path: &[u8],
    limit: usize,
) -> Result<bool, Error> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit
        || bytes.get(..6) != Some(b"\x7fELF\x02\x01")
        || bytes.get(18..20) != Some(&MACHINE.to_le_bytes())
    {
        return Err(Error::Invalid(
            "bundled guest library does not match its target ABI",
        ));
    }
    replace(vfs, path, &bytes)
}
fn replace(vfs: &mut Vfs, path: &[u8], bytes: &[u8]) -> Result<bool, Error> {
    replace_mode(vfs, path, bytes, 0o644)
}

/// Cold SDK replacement through the current namespace, including executable SDKs.
pub(crate) fn replace_mode(
    vfs: &mut Vfs,
    path: &[u8],
    bytes: &[u8],
    mode: u32,
) -> Result<bool, Error> {
    if let Ok(fd) = vfs.open_at(AT_FDCWD, path, 0, 0) {
        // VFS reads may be short (including its per-call transfer ceiling).
        // Compare in bounded chunks so large Gallium files keep their inode
        // on subsequent boots without allocating another library-sized copy.
        let current: Result<bool, trames_vfs::Errno> = (|| {
            let mut offset = 0;
            loop {
                let chunk = vfs.read(fd, (bytes.len() - offset + 1).min(1 << 20))?;
                if chunk.is_empty() {
                    return Ok(offset == bytes.len());
                }
                if bytes.get(offset..offset + chunk.len()) != Some(chunk.as_slice()) {
                    return Ok(false);
                }
                offset += chunk.len();
            }
        })();
        vfs.close(fd)?;
        if current == Ok(true) {
            if mode == 0o755 {
                let stat = vfs.stat_at(AT_FDCWD, path)?;
                if u32::from_le_bytes(stat[16..20].try_into().unwrap()) & 0o7777 != mode {
                    vfs.chmod_at(AT_FDCWD, path, mode)?;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
    }
    // SDK paths belong to the caller's current mount/chroot namespace. The
    // embedding import API addresses private storage and cannot install into a
    // host grant, mounted filesystem or directory alias.
    for index in 1..path.len() {
        if path[index] == b'/' {
            match vfs.mkdir_at(AT_FDCWD, &path[..index], 0o755) {
                Ok(()) | Err(Errno(17)) => (),
                Err(error) => return Err(error.into()),
            }
        }
    }
    let mut staging = None;
    for _ in 0..128 {
        let mut candidate = path.to_vec();
        candidate.extend_from_slice(
            format!(
                ".trames-icd-{}.new",
                NEXT_STAGING.fetch_add(1, Ordering::Relaxed)
            )
            .as_bytes(),
        );
        match vfs.open_at(AT_FDCWD, &candidate, 0xc1, mode) {
            Ok(fd) => {
                staging = Some((candidate, fd));
                break;
            }
            Err(Errno(17)) => (),
            Err(error) => return Err(error.into()),
        }
    }
    let (staging, fd) = staging.ok_or(Error::Invalid("Vulkan staging names exhausted"))?;
    let written: Result<(), Errno> = (|| {
        for chunk in bytes.chunks(65536) {
            let mut remaining = chunk;
            while !remaining.is_empty() {
                let count = vfs.write(fd, remaining)?;
                if count == 0 {
                    return Err(Errno(5));
                }
                remaining = &remaining[count..];
            }
        }
        if mode == 0o755 {
            vfs.chown_fd(fd, 0, 0)?;
            vfs.chmod_fd(fd, mode)?;
        }
        vfs.sync_fd(fd, false)
    })();
    let closed = vfs.close(fd);
    let result = written
        .and(closed)
        .and_then(|()| vfs.rename_at(AT_FDCWD, &staging, AT_FDCWD, path, 0));
    if result.is_err() {
        let _ = vfs.unlink_at(AT_FDCWD, &staging, false);
    }
    result?;
    Ok(true)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_driver_is_visible_to_rdd_only_on_the_graphics_search_path() {
        let graphics = format!("LD_LIBRARY_PATH={ZINK_LIBRARY_PATH}:/opt/lib");
        let mut env = vec![graphics.clone()];
        add_vaapi_environment(&mut env);
        assert_eq!(env[0], format!("{graphics}:/usr/local/lib/dri"));
        assert_eq!(env[1], "LIBVA_DRIVER_NAME=trames");
        assert_eq!(env[2], "LIBVA_DRIVERS_PATH=/usr/local/lib/dri");

        let mut video_only = Vec::new();
        add_vaapi_environment(&mut video_only);
        assert_eq!(video_only, env[1..]);

        let mut existing = vec![env[0].clone()];
        add_vaapi_environment(&mut existing);
        assert_eq!(existing, env);
    }

    fn library() -> Vec<u8> {
        use trames_elf::GuestAbi;
        // Installation checks the same signed-bundle header as the embedding;
        // this fixture is never executed or passed to a native driver.
        let mut bytes = vec![0; 64];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[18..20].copy_from_slice(&crate::SelectedAbi::ELF_MACHINE.to_le_bytes());
        bytes
    }
    fn vulkan_library() -> Vec<u8> {
        use trames_elf::GuestAbi;
        let mut bytes = library();
        bytes[18..20].copy_from_slice(&crate::SelectedAbi::ELF_MACHINE.to_le_bytes());
        bytes
    }
    fn read(vfs: &mut Vfs, path: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        vfs.export_writer(path, &mut bytes).unwrap();
        bytes
    }
    #[cfg(unix)]
    #[test]
    fn sdk_installers_follow_host_mount_chroot_and_directory_aliases() {
        use std::os::unix::fs::{symlink, MetadataExt};
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = Scratch(std::env::temp_dir().join(format!(
            "trames-sdk-namespace-{}-{}",
            std::process::id(),
            NEXT_STAGING.fetch_add(1, Ordering::Relaxed)
        )));
        std::fs::create_dir(&root.0).unwrap();
        std::fs::create_dir_all(root.0.join("assets/lib")).unwrap();
        std::fs::write(root.0.join("assets/lib/user-data"), b"keep").unwrap();
        symlink("assets", root.0.join("usr")).unwrap();
        let mut vfs = Vfs::default();
        vfs.mkdir_at(AT_FDCWD, b"/guest", 0o755).unwrap();
        vfs.mount_host(b"/guest", &root.0, false).unwrap();
        vfs.chroot(b"/guest").unwrap();
        vfs.chdir(b"/").unwrap();
        let bytes = vulkan_library();
        assert!(install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap());
        let path = root.0.join("assets/lib/libtrames_vulkan_icd.so");
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::read(root.0.join("assets/share/vulkan/icd.d/trames.json")).unwrap(),
            JSON
        );
        assert!(!install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        let bytes = library();
        assert!(install_zink_egl(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert!(install_vaapi_driver(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert!(install_video_codec(&mut bytes.as_slice(), &mut vfs, "libavcodec.so.61").unwrap());
        assert_eq!(
            std::fs::read(root.0.join("assets/local/lib/libEGL.so.1")).unwrap(),
            bytes
        );
        assert_eq!(
            std::fs::read(root.0.join("assets/local/lib/dri/trames_drv_video.so")).unwrap(),
            bytes
        );
        assert_eq!(
            std::fs::read(root.0.join("assets/local/lib/libavcodec.so.61")).unwrap(),
            bytes
        );
        assert_eq!(
            std::fs::read(root.0.join("assets/lib/user-data")).unwrap(),
            b"keep"
        );
    }
    #[test]
    fn refreshes_old_instance_manifest_without_replacing_identical_library() {
        let mut vfs = Vfs::default();
        let bytes = vulkan_library();
        vfs.import_file(LIBRARY, bytes.clone()).unwrap();
        vfs.import_file(
            MANIFEST,
            String::from_utf8(JSON.to_vec())
                .unwrap()
                .replace("1.1.0", "1.0.0")
                .into_bytes(),
        )
        .unwrap();
        let inode = vfs.stat_at(AT_FDCWD, LIBRARY).unwrap();
        assert!(install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert_eq!(read(&mut vfs, MANIFEST), JSON);
        assert_eq!(
            &inode[8..16],
            &vfs.stat_at(AT_FDCWD, LIBRARY).unwrap()[8..16]
        );
        assert!(!install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap());
    }
    #[test]
    fn repeated_install_keeps_inodes_updates_bundles_and_preserves_user_files() {
        let mut vfs = Vfs::default();
        vfs.import_file(b"/root/user-data", b"keep".to_vec())
            .unwrap();
        let mut bytes = vulkan_library();
        assert!(install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap());
        let before = vfs.stat_at(AT_FDCWD, LIBRARY).unwrap();
        let manifest = vfs.stat_at(AT_FDCWD, MANIFEST).unwrap();
        assert!(!install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert_eq!(
            &before[8..16],
            &vfs.stat_at(AT_FDCWD, LIBRARY).unwrap()[8..16]
        );
        bytes.push(42);
        assert!(install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert_eq!(read(&mut vfs, LIBRARY), bytes);
        assert_eq!(
            &manifest[8..16],
            &vfs.stat_at(AT_FDCWD, MANIFEST).unwrap()[8..16]
        );
        assert_eq!(read(&mut vfs, b"/root/user-data"), b"keep");
        vfs.unlink_at(AT_FDCWD, MANIFEST, false).unwrap();
        assert!(install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert_eq!(read(&mut vfs, MANIFEST), JSON);
        vfs.unlink_at(AT_FDCWD, LIBRARY, false).unwrap();
        vfs.symlink_at(b"/root/user-data", AT_FDCWD, LIBRARY)
            .unwrap();
        install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap();
        assert_eq!(read(&mut vfs, b"/root/user-data"), b"keep");
        assert_eq!(read(&mut vfs, LIBRARY), bytes);
        assert!(install_vulkan_icd(&mut b"bad".as_slice(), &mut vfs).is_err());
        assert_eq!(read(&mut vfs, LIBRARY), bytes);
    }
    #[test]
    fn wrong_architecture_vulkan_icd_preserves_installed_library_and_manifest() {
        use trames_elf::GuestAbi;
        let mut vfs = Vfs::default();
        let bytes = vulkan_library();
        install_vulkan_icd(&mut bytes.as_slice(), &mut vfs).unwrap();
        let mut wrong = bytes.clone();
        let other: u16 = if crate::SelectedAbi::ELF_MACHINE == 183 {
            62
        } else {
            183
        };
        wrong[18..20].copy_from_slice(&other.to_le_bytes());
        assert!(install_vulkan_icd(&mut wrong.as_slice(), &mut vfs).is_err());
        assert_eq!(read(&mut vfs, LIBRARY), bytes);
        assert_eq!(read(&mut vfs, MANIFEST), JSON);
    }
    #[test]
    fn egl_adapter_install_is_atomic_and_keeps_apk_owned_mesa() {
        let mut vfs = Vfs::default();
        let apk = b"original signed Mesa package";
        vfs.import_file(b"/usr/lib/libEGL.so.1", apk.to_vec())
            .unwrap();
        let mut bytes = library();
        let path = b"/usr/local/lib/libEGL.so.1";
        assert!(install_zink_egl(&mut bytes.as_slice(), &mut vfs).unwrap());
        let first = vfs.stat_at(AT_FDCWD, path).unwrap();
        assert!(!install_zink_egl(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert_eq!(&first[8..16], &vfs.stat_at(AT_FDCWD, path).unwrap()[8..16]);
        bytes.push(1);
        assert!(install_zink_egl(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert!(install_zink_egl(&mut b"invalid".as_slice(), &mut vfs).is_err());
        assert_eq!(read(&mut vfs, path), bytes);
        assert_eq!(read(&mut vfs, b"/usr/lib/libEGL.so.1"), apk);
    }
    #[test]
    fn paired_gallium_can_exceed_the_small_icd_limit_and_keeps_package_files() {
        let mut vfs = Vfs::default();
        let apk = b"original distro Gallium";
        vfs.import_file(b"/usr/lib/libgallium-25.1.9.so", apk.to_vec())
            .unwrap();
        let mut bytes = library();
        bytes.resize(LIMIT + 1, 0);
        let path = b"/usr/local/lib/libgallium-25.1.9.so";
        assert!(install_zink_gallium(&mut bytes.as_slice(), &mut vfs).unwrap());
        let first = vfs.stat_at(AT_FDCWD, path).unwrap();
        assert!(!install_zink_gallium(&mut bytes.as_slice(), &mut vfs).unwrap());
        assert_eq!(&first[8..16], &vfs.stat_at(AT_FDCWD, path).unwrap()[8..16]);
        assert!(install_zink_gallium(&mut b"invalid".as_slice(), &mut vfs).is_err());
        assert_eq!(read(&mut vfs, path), bytes);
        assert_eq!(read(&mut vfs, b"/usr/lib/libgallium-25.1.9.so"), apk);
    }
    #[test]
    fn optional_mesa_pair_is_target_selected_bounded_and_separate_from_distro() {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = Scratch(std::env::temp_dir().join(format!(
            "trames-mesa-pair-{}-{}",
            std::process::id(),
            NEXT_STAGING.fetch_add(1, Ordering::Relaxed)
        )));
        let bundle = root.0.join(crate::guest_assets::BUNDLE_ARCH).join("musl");
        std::fs::create_dir_all(&bundle).unwrap();
        let mut vfs = Vfs::default();
        vfs.import_file(crate::MUSL_LOADER, library()).unwrap();
        vfs.import_file(b"/usr/lib/libEGL.so.1", b"distro EGL".to_vec())
            .unwrap();
        assert!(!prepare_zink(&root.0, &mut vfs).unwrap());
        let egl = library();
        std::fs::write(bundle.join("libEGL.so.1"), &egl).unwrap();
        assert!(prepare_zink(&root.0, &mut vfs).is_err());
        assert!(!crate::guest_assets::exists(&mut vfs, ZINK_EGL).unwrap());
        let mut gallium = library();
        gallium.resize(LIMIT + 1, 0);
        std::fs::write(bundle.join("libgallium-25.1.9.so"), &gallium).unwrap();
        assert!(prepare_zink(&root.0, &mut vfs).unwrap());
        assert_eq!(read(&mut vfs, ZINK_EGL), egl);
        assert_eq!(read(&mut vfs, ZINK_GALLIUM), gallium);
        let inode = vfs.stat_at(AT_FDCWD, ZINK_GALLIUM).unwrap();
        assert!(prepare_zink(&root.0, &mut vfs).unwrap());
        assert_eq!(
            &inode[8..16],
            &vfs.stat_at(AT_FDCWD, ZINK_GALLIUM).unwrap()[8..16]
        );
        std::fs::remove_file(bundle.join("libEGL.so.1")).unwrap();
        std::fs::remove_file(bundle.join("libgallium-25.1.9.so")).unwrap();
        assert!(prepare_zink(&root.0, &mut vfs).unwrap());
        assert_eq!(read(&mut vfs, b"/usr/lib/libEGL.so.1"), b"distro EGL");
        vfs.unlink_at(AT_FDCWD, ZINK_GALLIUM, false).unwrap();
        assert!(prepare_zink(&root.0, &mut vfs).is_err());
    }
    #[test]
    fn glibc_zink_uses_a_private_glvnd_vendor_and_revalidates_it() {
        let root = std::env::temp_dir().join(format!(
            "trames-mesa-glvnd-{}-{}",
            std::process::id(),
            NEXT_STAGING.fetch_add(1, Ordering::Relaxed)
        ));
        let bundle = root.join(crate::guest_assets::BUNDLE_ARCH).join("glibc");
        std::fs::create_dir_all(&bundle).unwrap();
        let mut vfs = Vfs::default();
        vfs.import_file(crate::guest_assets::GLIBC_LOADER, library())
            .unwrap();
        let vendor = library();
        std::fs::write(bundle.join("libEGL_mesa.so.0"), &vendor).unwrap();
        assert!(prepare_zink(&root, &mut vfs).is_err());
        std::fs::write(bundle.join("libEGL.so.1"), library()).unwrap();
        std::fs::write(bundle.join("libgallium-25.1.9.so"), library()).unwrap();
        assert!(prepare_zink(&root, &mut vfs).unwrap());
        assert_eq!(read(&mut vfs, ZINK_VENDOR), vendor);
        assert_eq!(
            read(&mut vfs, ZINK_VENDOR_MANIFEST.as_bytes()),
            ZINK_VENDOR_JSON
        );
        std::fs::remove_dir_all(&root).unwrap();
        vfs.unlink_at(AT_FDCWD, ZINK_VENDOR_MANIFEST.as_bytes(), false)
            .unwrap();
        assert!(prepare_zink(&root, &mut vfs).unwrap());
        assert_eq!(
            read(&mut vfs, ZINK_VENDOR_MANIFEST.as_bytes()),
            ZINK_VENDOR_JSON
        );
        vfs.unlink_at(AT_FDCWD, ZINK_VENDOR, false).unwrap();
        assert!(prepare_zink(&root, &mut vfs).is_err());
    }
    #[test]
    fn wrong_architecture_mesa_preserves_installed_pair() {
        use trames_elf::GuestAbi;
        let mut vfs = Vfs::default();
        let bytes = library();
        install_zink_egl(&mut bytes.as_slice(), &mut vfs).unwrap();
        install_zink_gallium(&mut bytes.as_slice(), &mut vfs).unwrap();
        let mut wrong = bytes.clone();
        let other: u16 = if crate::SelectedAbi::ELF_MACHINE == 183 {
            62
        } else {
            183
        };
        wrong[18..20].copy_from_slice(&other.to_le_bytes());
        assert!(install_zink_egl(&mut wrong.as_slice(), &mut vfs).is_err());
        assert!(install_zink_gallium(&mut wrong.as_slice(), &mut vfs).is_err());
        assert_eq!(read(&mut vfs, b"/usr/local/lib/libEGL.so.1"), bytes);
        assert_eq!(
            read(&mut vfs, b"/usr/local/lib/libgallium-25.1.9.so"),
            bytes
        );
    }
    #[test]
    fn alsa_plugin_installs_for_musl_and_glibc_and_preserves_custom_asound_conf() {
        use trames_elf::GuestAbi;
        let mut vfs = Vfs::default();
        let mut bytes = library();
        bytes[18..20].copy_from_slice(&crate::SelectedAbi::ELF_MACHINE.to_le_bytes());
        assert!(install_alsa_plugin(&mut bytes.as_slice(), &mut vfs, false).unwrap());
        assert_eq!(read(&mut vfs, ALSA_PLUGIN_MUSL), bytes);
        assert_eq!(read(&mut vfs, ALSA_CONF), ALSA_SYSTEM_CONF);
        assert!(!install_alsa_plugin(&mut bytes.as_slice(), &mut vfs, false).unwrap());

        let mut glibc_vfs = Vfs::default();
        let custom = b"pcm.!default { type null }\n";
        glibc_vfs.import_file(ALSA_CONF, custom.to_vec()).unwrap();
        assert!(install_alsa_plugin(&mut bytes.as_slice(), &mut glibc_vfs, true).unwrap());
        assert_eq!(read(&mut glibc_vfs, ALSA_PLUGIN_GLIBC), bytes);
        assert_eq!(read(&mut glibc_vfs, ALSA_CONF), custom);
        let mut wrong = bytes.clone();
        let other: u16 = if crate::SelectedAbi::ELF_MACHINE == 183 {
            62
        } else {
            183
        };
        wrong[18..20].copy_from_slice(&other.to_le_bytes());
        assert!(install_alsa_plugin(&mut wrong.as_slice(), &mut glibc_vfs, true).is_err());
        assert_eq!(read(&mut glibc_vfs, ALSA_PLUGIN_GLIBC), bytes);
        assert_eq!(read(&mut glibc_vfs, ALSA_CONF), custom);
    }
}

#[cfg(test)]
mod assets_tests;
