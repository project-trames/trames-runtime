// SPDX-License-Identifier: GPL-3.0-or-later
//! Thin FFI for the trusted ABI monitors. The normal Rust embedding can
//! own Device directly. Only the host command line can authorize a store.
#[path = "session_disk/ethernet.rs"]
mod ethernet;

use std::{
    ffi::{c_char, CStr},
    path::Path,
    slice,
};
use trames_vfs::{
    disk_provider::device::{Device, Packet, VERSION},
    fuse::NativeFilesystem,
    Errno,
};

type Ports = Vec<(u32, std::net::SocketAddr, u16)>;
type Mounts = Vec<(String, std::path::PathBuf, bool)>;

struct Export {
    target: String,
    readonly: bool,
    backend: Box<dyn NativeFilesystem>,
}

pub struct Devices {
    disk: Device,
    host: bool,
    ports: Ports,
    exports: Vec<Export>,
}

impl Devices {
    fn open(
        path: &Path,
        initialize: bool,
        grants: &[u8],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (host, ports, mounts): (bool, Ports, Mounts) = if grants.is_empty() {
            Default::default()
        } else {
            serde_json::from_slice(grants)?
        };
        if !host && !ports.is_empty() {
            return Err("invalid port grant".into());
        }
        let mut exports = Vec::new();
        for (target, path, readonly) in mounts {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            let backend = Box::new(trames_vfs::directory_export::Share::open_root(
                &path, readonly,
            )?);
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            let backend: Box<dyn NativeFilesystem> =
                return Err("directory exports unavailable".into());
            exports.push(Export {
                target,
                readonly,
                backend,
            });
        }
        Ok(Self {
            disk: Device::open(path, None, initialize)?,
            host,
            ports,
            exports,
        })
    }

    fn export(
        &self,
        index: u64,
        [op, node, length]: [u64; 3],
        buffer: &mut [u8],
    ) -> Result<[u64; 3], Errno> {
        let export = self.exports.get(index as usize).ok_or(Errno(19))?;
        let op = u32::try_from(op).map_err(|_| Errno(22))?;
        let reply;
        let bytes = if op == 0 {
            export.target.as_bytes()
        } else {
            // Snapshot guest-owned bytes before parsing a variable-length request.
            let body = buffer.get(..length as usize).ok_or(Errno(22))?.to_vec();
            if matches!(op, 15 | 28)
                && u32::from_le_bytes(body.get(16..20).ok_or(Errno(22))?.try_into().unwrap())
                    as usize
                    > buffer.len()
            {
                return Err(Errno(22));
            }
            reply = export.backend.request(op, node, &body)?;
            &reply
        };
        buffer
            .get_mut(..bytes.len())
            .ok_or(Errno(75))?
            .copy_from_slice(bytes);
        Ok([bytes.len() as u64, export.readonly as u64, 0])
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn session_export_count(devices: &Devices) -> usize {
    devices.exports.len()
}

#[unsafe(no_mangle)]
pub extern "C" fn session_disk_version() -> u64 {
    VERSION
}

/// # Safety
/// path is a valid, NUL-terminated monitor argument.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_disk_open(
    path: *const c_char,
    initialize: bool,
    grants: *const u8,
    size: usize,
) -> *mut Devices {
    // SAFETY: caller retains argv for the duration of the call.
    let Ok(path) = (unsafe { CStr::from_ptr(path) }).to_str() else {
        return std::ptr::null_mut();
    };
    // SAFETY: the monitor owns the private record through this synchronous call.
    let grants = if size == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(grants, size) }
    };
    match Devices::open(Path::new(path), initialize, grants) {
        Ok(d) => Box::into_raw(Box::new(d)),
        Err(e) => {
            eprintln!("disk grant failed {e}");
            std::ptr::null_mut()
        }
    }
}
/// # Safety
/// device remains live. base points into an aligned window assigned to a
/// stopped vCPU. The host supplies its size independent of guest RAM data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_disk_submit(device: &Devices, base: *mut Packet, size: usize) {
    let header = size_of::<Packet>();
    assert!(size >= header);
    // SAFETY: CPU is stopped, the window is exclusively owned, and the
    // header has no invalid bit patterns. Never follow guest pointers.
    unsafe {
        let mut packet = base.read_volatile();
        let data = slice::from_raw_parts_mut(base.add(1).cast(), size - header);
        // ABI test monitor only. Simulate loss of the entire process on
        // either side of the commit without a guest-visible test syscall.
        let cut = packet
            .request
            .is_install_publication()
            .then(|| std::env::var_os("TRAMES_TEST_INSTALL_CUT"))
            .flatten();
        if cut.as_deref() == Some(std::ffi::OsStr::new("before")) {
            std::process::exit(81);
        }
        if let Some((index, args)) = packet.request.export_args() {
            let response = data
                .get_mut(..packet.length as usize)
                .ok_or(Errno(22))
                .and_then(|window| device.export(index, args, window));
            match response {
                Ok(reply) => {
                    packet.reply = reply;
                    packet.error = 0;
                }
                Err(e) => packet.error = e.0.into(),
            }
        } else {
            device.disk.submit(&mut packet, data);
        }
        if packet.error == 0 && cut.as_deref() == Some(std::ffi::OsStr::new("after")) {
            std::process::exit(82);
        }
        base.write_volatile(packet);
    }
}
/// # Safety
/// The monitor passes the live owner once, after all CPUs stop.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_disk_close(device: *mut Devices) {
    // SAFETY: unique owner from session_disk_open.
    unsafe { drop(Box::from_raw(device)) }
}
