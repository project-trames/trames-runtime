// SPDX-License-Identifier: GPL-3.0-or-later
//! GPU users retain the original AHardwareBuffer. Only gralloc CPU locks
//! synchronize the stable guest pages with the transient NDK mapping.
use super::*;
use core::{
    ffi::c_void,
    ptr::{self, NonNull},
};
use std::sync::{Mutex, OnceLock};

#[repr(C)]
#[derive(Default)]
struct Desc {
    width: u32,
    height: u32,
    layers: u32,
    format: u32,
    usage: u64,
    stride: u32,
    rfu0: u32,
    rfu1: u64,
}
const CPU: u64 = 3 | (3 << 4); // CPU_READ_OFTEN | CPU_WRITE_OFTEN
const USAGE: u64 = CPU | (1 << 8) | (1 << 9); // GPU_SAMPLED_IMAGE | GPU_COLOR_OUTPUT
#[link(name = "android")]
unsafe extern "C" {
    fn AHardwareBuffer_allocate(desc: *const Desc, out: *mut *mut c_void) -> i32;
    fn AHardwareBuffer_describe(buffer: *const c_void, out: *mut Desc);
    fn AHardwareBuffer_release(buffer: *mut c_void);
    fn AHardwareBuffer_lock(
        buffer: *mut c_void,
        usage: u64,
        fence: i32,
        rect: *const c_void,
        out: *mut *mut u8,
    ) -> i32;
    fn AHardwareBuffer_unlock(buffer: *mut c_void, fence: *mut i32) -> i32;
}

#[derive(Clone, Default)]
pub struct Context;
pub struct AndroidBuffer {
    raw: NonNull<c_void>,
    pub info: ImageInfo,
}
// SAFETY: the NDK reference is thread independent. Raw CPU mappings
// never escape the single lock owner and are not exposed as guest pages.
unsafe impl Send for AndroidBuffer {}
unsafe impl Sync for AndroidBuffer {}
impl core::fmt::Debug for AndroidBuffer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.info.fmt(f)
    }
}
impl AndroidBuffer {
    /// Borrowed for native import only. The caller must retain this owner.
    pub fn as_ptr(&self) -> *mut c_void {
        self.raw.as_ptr()
    }
}
impl Drop for AndroidBuffer {
    fn drop(&mut self) {
        unsafe { AHardwareBuffer_release(self.as_ptr()) }
    }
}
struct Plane {
    buffer: Arc<AndroidBuffer>,
    cpu: OnceLock<Arc<crate::cpu::Plane>>,
    locked: Mutex<Option<Lock>>,
}
struct Lock {
    buffer: Arc<AndroidBuffer>,
    address: Option<NonNull<u8>>,
}
// SAFETY: serialized by Plane.locked. NDK permits unlocking on another thread.
unsafe impl Send for Lock {}
impl Lock {
    fn finish(&mut self) -> io::Result<()> {
        if self.address.take().is_none() {
            return Ok(());
        }
        status(unsafe { AHardwareBuffer_unlock(self.buffer.as_ptr(), ptr::null_mut()) })
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
fn status(rc: i32) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc.saturating_abs()))
    }
}
impl Context {
    pub fn allocate(&self, format: Format, width: u32, height: u32) -> io::Result<Arc<dyn Image>> {
        if width == 0 || height == 0 {
            return Err(io::Error::from_raw_os_error(22));
        }
        let id = match format {
            Format::Rgba8 => 1,
            Format::Bgra8 => 5,
            _ => return Err(io::Error::from_raw_os_error(95)),
        };
        let desc = Desc {
            width,
            height,
            layers: 1,
            format: id,
            usage: USAGE,
            ..Default::default()
        };
        let mut raw = ptr::null_mut();
        status(unsafe { AHardwareBuffer_allocate(&desc, &mut raw) })?;
        let raw = NonNull::new(raw).ok_or_else(|| io::Error::from_raw_os_error(12))?;
        let mut actual = Desc::default();
        unsafe { AHardwareBuffer_describe(raw.as_ptr(), &mut actual) };
        let pitch = u64::from(actual.stride) * 4;
        let size = pitch.checked_mul(height.into()).unwrap_or(0);
        if actual.width != width
            || actual.height != height
            || actual.layers != 1
            || actual.format != id
            || actual.stride < width
            || size == 0
            || size > isize::MAX as u64
        {
            unsafe { AHardwareBuffer_release(raw.as_ptr()) };
            return Err(io::Error::from_raw_os_error(22));
        }
        Ok(Arc::new(Plane {
            buffer: Arc::new(AndroidBuffer {
                raw,
                info: ImageInfo {
                    width,
                    height,
                    format,
                    pitch,
                    size,
                },
            }),
            cpu: Default::default(),
            locked: Default::default(),
        }))
    }
    pub fn display_texture(image: &dyn Image) -> io::Result<Arc<Texture>> {
        let buffer = image
            .android_buffer()
            .ok_or_else(|| io::Error::from_raw_os_error(95))?;
        Ok(Arc::new(Texture {
            handle: NativeHandle::Android(buffer.clone()),
            _owner: buffer,
        }))
    }
    /// # Safety
    /// Apple pixel buffers are unsupported and never dereferenced.
    pub unsafe fn pixel_buffer_plane(&self, _: usize, _: u32) -> io::Result<Arc<dyn Image>> {
        Err(io::Error::from_raw_os_error(95))
    }
}
impl Plane {
    fn pages(&self) -> io::Result<&Arc<crate::cpu::Plane>> {
        if let Some(p) = self.cpu.get() {
            return Ok(p);
        }
        let size = self.buffer.info.size as usize;
        let bytes = size.next_multiple_of(trames_memory::host_mapping_granule());
        let file = trames_memory::anonymous_file(Default::default())?;
        file.set_len(bytes)?;
        // SAFETY: stable zero-initialized pages, never pointing into a released NDK lock.
        let mapping =
            unsafe { trames_memory::SharedMapping::from_shared_file(file.map(0, bytes)?) };
        let plane = unsafe { crate::cpu::Plane::from_mapping(mapping, size) };
        Ok(self.cpu.get_or_init(|| Arc::new(plane)))
    }
    fn copy(&self, lock: &Lock, to_guest: bool) -> io::Result<()> {
        let info = self.info();
        let pages = self.pages()?;
        let step = trames_memory::PAGE_SIZE as usize;
        let mut temp = [0u8; trames_memory::PAGE_SIZE as usize];
        for y in 0..info.height as usize {
            let mut pos = y * info.pitch as usize;
            let end = pos + info.width as usize * 4;
            while pos < end {
                let off = pos % step;
                let n = (end - pos).min(step - off);
                let page = pages.source((pos - off) as u64, step as u64)?;
                // SAFETY: only visible bytes in this locked row, never padding.
                let ptr = unsafe { lock.address.unwrap().as_ptr().add(pos) };
                if to_guest {
                    unsafe { ptr::copy_nonoverlapping(ptr, temp.as_mut_ptr(), n) };
                    page.write(off, &temp[..n])
                        .map_err(|_| io::Error::from_raw_os_error(5))?;
                } else {
                    page.read(off, &mut temp[..n])
                        .map_err(|_| io::Error::from_raw_os_error(5))?;
                    unsafe { ptr::copy_nonoverlapping(temp.as_ptr(), ptr, n) };
                }
                pos += n;
            }
        }
        Ok(())
    }
}
// SAFETY: the CPU view has stable backing, and display and Vulkan both
// retain the original buffer independently of the guest descriptor.
unsafe impl Image for Plane {
    fn info(&self) -> ImageInfo {
        self.buffer.info
    }
    fn android_buffer(&self) -> Option<Arc<AndroidBuffer>> {
        Some(self.buffer.clone())
    }
    fn cpu_source(&self, offset: u64, len: u64) -> io::Result<Arc<dyn trames_memory::PageBacking>> {
        self.pages()?.source(offset, len)
    }
    fn cpu_access(&self, begin: bool) -> io::Result<()> {
        let mut active = self.locked.lock().unwrap();
        if begin {
            if active.is_some() {
                return Err(io::Error::from_raw_os_error(16));
            }
            let mut ptr = ptr::null_mut();
            status(unsafe {
                AHardwareBuffer_lock(self.buffer.as_ptr(), CPU, -1, ptr::null(), &mut ptr)
            })?;
            let Some(address) = NonNull::new(ptr) else {
                unsafe {
                    AHardwareBuffer_unlock(self.buffer.as_ptr(), ptr::null_mut());
                }
                return Err(io::Error::from_raw_os_error(5));
            };
            let lock = Lock {
                buffer: self.buffer.clone(),
                address: Some(address),
            };
            self.copy(&lock, true)?;
            *active = Some(lock);
            Ok(())
        } else {
            let mut lock = active
                .take()
                .ok_or_else(|| io::Error::from_raw_os_error(22))?;
            self.copy(&lock, false)?;
            lock.finish()
        }
    }
}
