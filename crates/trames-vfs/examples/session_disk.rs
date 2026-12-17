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
use trames_vfs::disk_provider::device::{Device, Packet, VERSION};

#[unsafe(no_mangle)]
pub extern "C" fn session_disk_version() -> u64 {
    VERSION
}

/// # Safety
/// path is a valid, NUL-terminated monitor argument.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_disk_open(path: *const c_char, initialize: bool) -> *mut Device {
    // SAFETY: caller retains argv for the duration of the call.
    let Ok(path) = (unsafe { CStr::from_ptr(path) }).to_str() else {
        return std::ptr::null_mut();
    };
    match Device::open(Path::new(path), None, initialize) {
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
pub unsafe extern "C" fn session_disk_submit(device: &Device, base: *mut Packet, size: usize) {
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
        device.submit(&mut packet, data);
        if packet.error == 0 && cut.as_deref() == Some(std::ffi::OsStr::new("after")) {
            std::process::exit(82);
        }
        base.write_volatile(packet);
    }
}
/// # Safety
/// The monitor passes the live owner once, after all CPUs stop.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_disk_close(device: *mut Device) {
    // SAFETY: unique owner from session_disk_open.
    unsafe { drop(Box::from_raw(device)) }
}
