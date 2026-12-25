// SPDX-License-Identifier: GPL-3.0-or-later
//! Lazy NT-backed Android display storage. Bind to the first Vulkan importer's
//! adapter. CPU-only buffers do not require a device until presentation.
use super::*;
use core::ffi::c_void;
use std::sync::Mutex;
unsafe extern "C" {
    fn trames_plane_create(
        luid: *const u8,
        w: u32,
        h: u32,
        format: u32,
        pitch: u32,
        data: *const u8,
        handle: *mut usize,
        actual: *mut u64,
    ) -> *mut c_void;
    fn trames_plane_free(plane: *mut c_void);
    fn trames_plane_rows(
        plane: *mut c_void,
        y: u32,
        rows: u32,
        pitch: u32,
        data: *mut u8,
        write: bool,
    ) -> bool;
}
struct DevicePlane(*mut c_void);
// SAFETY: immutable D3D resource; immediate context calls are serialized by
// the adapter. The final Texture lease closes the handle and releases COM.
unsafe impl Send for DevicePlane {}
unsafe impl Sync for DevicePlane {}
impl Drop for DevicePlane {
    fn drop(&mut self) {
        unsafe { trames_plane_free(self.0) }
    }
}
#[derive(Default)]
struct Storage {
    cpu: Vec<u8>,
    native: Option<([u8; 8], Arc<DevicePlane>, Arc<Texture>)>,
}
struct Plane {
    info: ImageInfo,
    storage: Mutex<Storage>,
}
pub(super) fn allocate(format: Format, width: u32, height: u32) -> io::Result<Arc<dyn Image>> {
    if !matches!(format, Format::Rgba8 | Format::Bgra8)
        || width == 0
        || height == 0
        || width > 16384
        || height > 16384
    {
        return Err(io::Error::from_raw_os_error(22));
    }
    let pitch = u64::from(width) * 4;
    Ok(Arc::new(Plane {
        info: ImageInfo {
            width,
            height,
            format,
            pitch,
            size: pitch * u64::from(height),
        },
        storage: Mutex::default(),
    }))
}
// SAFETY: no external CPU aliases; device exports retain the very same
// texture. Only explicit gralloc transfers can access the staging rows.
unsafe impl Image for Plane {
    fn info(&self) -> ImageInfo {
        self.info
    }
    unsafe fn native_texture(&self, device: NativeDevice) -> io::Result<Arc<Texture>> {
        let requested = match device {
            NativeDevice::D3D11(id) => Some(id),
            NativeDevice::Display => None,
            _ => return Err(io::Error::from_raw_os_error(95)),
        };
        let mut s = self.storage.lock().unwrap();
        if let Some((id, _, texture)) = &s.native {
            if requested.is_some_and(|r| r != *id) {
                return Err(io::Error::from_raw_os_error(95));
            }
            return Ok(texture.clone());
        }
        let i = self.info;
        let mut handle = 0;
        let mut actual = 0;
        let initial = if s.cpu.is_empty() {
            core::ptr::null()
        } else {
            s.cpu.as_ptr()
        };
        // SAFETY: the full optional initial allocation and outputs stay live
        // through the synchronous creation call. No native code keeps them.
        let p = unsafe {
            trames_plane_create(
                requested.as_ref().map_or(core::ptr::null(), |r| r.as_ptr()),
                i.width,
                i.height,
                i.format as u32,
                i.pitch as u32,
                initial,
                &mut handle,
                &mut actual,
            )
        };
        if p.is_null() {
            return Err(io::Error::from_raw_os_error(5));
        }
        let lease = Arc::new(DevicePlane(p));
        let texture = Arc::new(unsafe {
            Texture::retained(NativeHandle::D3D11Texture(handle), lease.clone())
        });
        s.native = Some((actual.to_ne_bytes(), lease, texture.clone()));
        s.cpu = Vec::new();
        Ok(texture)
    }
    fn transfer(&self, offset: u64, bytes: &mut [u8], write: bool) -> io::Result<()> {
        let i = self.info;
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|n| *n <= i.size)
            .ok_or_else(|| io::Error::from_raw_os_error(22))?;
        if bytes.is_empty() {
            return Ok(());
        }
        let mut s = self.storage.lock().unwrap();
        let Some((_, lease, _)) = &s.native else {
            if s.cpu.is_empty() {
                s.cpu
                    .try_reserve_exact(i.size as usize)
                    .map_err(|_| io::Error::from_raw_os_error(12))?;
                s.cpu.resize(i.size as usize, 0);
            }
            let chunk = &mut s.cpu[offset as usize..end as usize];
            if write {
                chunk.copy_from_slice(bytes)
            } else {
                bytes.copy_from_slice(chunk)
            }
            return Ok(());
        };
        let y = offset / i.pitch;
        let rows = end.div_ceil(i.pitch) - y;
        let mut block = alloc::vec![0;(rows*i.pitch) as usize];
        let start = (offset % i.pitch) as usize;
        let chunk = start..start + bytes.len();
        // SAFETY: range checked above and rounded out to complete texture rows.
        let copy = |data: &mut [u8], upload: bool| {
            if unsafe {
                trames_plane_rows(
                    lease.0,
                    y as u32,
                    rows as u32,
                    i.pitch as u32,
                    data.as_mut_ptr(),
                    upload,
                )
            } {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(5))
            }
        };
        if !write || bytes.len() != block.len() {
            copy(&mut block, false)?;
        }
        if write {
            block[chunk].copy_from_slice(bytes);
            copy(&mut block, true)
        } else {
            bytes.copy_from_slice(&block[chunk]);
            Ok(())
        }
    }
}
