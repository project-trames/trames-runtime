// SPDX-License-Identifier: GPL-3.0-or-later
//! Owned native image planes shared by video, Vulkan and guest FD resources.
#![no_std]
extern crate alloc;
#[cfg(not(target_os = "none"))]
extern crate std;
use alloc::sync::Arc;
use alloc::vec::Vec;
use trames_shared::io;
#[cfg(not(target_os = "none"))]
mod resource;
#[cfg(windows)]
mod windows;
#[cfg(not(target_os = "none"))]
pub fn display_image(format: Format, width: u32, height: u32) -> io::Result<Arc<dyn Image>> {
    #[cfg(windows)]
    {
        windows::allocate(format, width, height)
    }
    #[cfg(not(windows))]
    #[allow(clippy::default_constructed_unit_structs)]
    {
        Context::default().allocate(format, width, height)
    }
}
#[cfg(not(target_os = "none"))]
pub use resource::*;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Format {
    R8 = 9,
    Rg8 = 16,
    Rgba8 = 37,
    Bgra8 = 44,
}
impl Format {
    pub fn bytes(self) -> u32 {
        match self {
            Self::R8 => 1,
            Self::Rg8 => 2,
            _ => 4,
        }
    }
    pub fn fourcc(self) -> u32 {
        u32::from_le_bytes(match self {
            Self::R8 => *b"R8  ",
            Self::Rg8 => *b"GR88",
            Self::Rgba8 => *b"AB24",
            Self::Bgra8 => *b"AR24",
        })
    }
    pub fn from_vk(value: u32) -> Option<Self> {
        Some(match value {
            9 => Self::R8,
            16 => Self::Rg8,
            37 => Self::Rgba8,
            44 => Self::Bgra8,
            _ => return None,
        })
    }
}
#[derive(Clone, Copy, Debug)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub pitch: u64,
    pub size: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneLayout {
    pub object: usize,
    pub offset: u64,
    pub pitch: u64,
    pub width: u32,
    pub height: u32,
}
#[cfg(not(target_os = "none"))]
pub struct Texture {
    handle: NativeHandle,
    _owner: Arc<dyn Send + Sync>,
}
#[cfg(not(target_os = "none"))]
impl Texture {
    /// # Safety
    /// `handle` is a live, correctly tagged native texture capability. `owner` retains its storage and device;
    /// both outlive every GPU use for which this Texture is retained.
    pub unsafe fn retained(handle: NativeHandle, owner: Arc<dyn Send + Sync>) -> Self {
        Self {
            handle,
            _owner: owner,
        }
    }
    pub fn native_handle(&self) -> NativeHandle {
        self.handle.clone()
    }
    pub fn metal_handle(&self) -> io::Result<usize> {
        self.handle.metal_texture()
    }
}
/// # Safety
/// Implementations own all native storage. Info describes the actual row-linear
/// plane. Native exports alias the same owned bytes on the requested platform;
/// unsupported formats/devices fail explicitly, without pointer reinterpretation.
/// No guest pointer or descriptor-table borrow may be retained by an Image.
pub unsafe trait Image: Send + Sync {
    fn info(&self) -> ImageInfo;
    #[cfg(not(target_os = "none"))]
    /// # Safety
    /// `device` contains live platform handles retained by the caller throughout
    /// this call. A successful result independently retains its native resources.
    unsafe fn native_texture(&self, _device: NativeDevice) -> io::Result<Arc<Texture>> {
        Err(io::Error::from_raw_os_error(95))
    }
    /// Only Session decoder planes can identify a retained monitor frame.
    /// This comes from the original file, never from a Linux call argument.
    fn video_plane(&self) -> Option<(u64, u32)> {
        None
    }
    /// The original display allocation held by this file, never a user FD.
    fn display_token(&self) -> Option<u64> {
        None
    }
    #[cfg(target_os = "android")]
    fn android_buffer(&self) -> Option<Arc<AndroidBuffer>> {
        None
    }
    fn shared_mapping(&self) -> Option<trames_memory::SharedMapping> {
        None
    }
    #[cfg(unix)]
    fn dma_buf(&self) -> io::Result<Arc<DmaBuf>> {
        Err(io::Error::from_raw_os_error(95))
    }
    fn cpu_source(
        &self,
        _offset: u64,
        _length: u64,
    ) -> io::Result<Arc<dyn trames_memory::PageBacking>> {
        Err(io::Error::from_raw_os_error(95))
    }
    fn cpu_pages(
        &self,
        offset: u64,
        length: u64,
    ) -> io::Result<Vec<Arc<dyn trames_memory::PageBacking>>> {
        self.cpu_source(offset, length)?.pages(length).map_err(|e| {
            io::Error::from_raw_os_error(match e {
                trames_memory::MemoryError::BackingIo(errno) => errno as i32,
                _ => 12,
            })
        })
    }
    fn transfer(&self, offset: u64, bytes: &mut [u8], write: bool) -> io::Result<()> {
        self.cpu_access(true)?;
        let result = plane_bytes(self, offset, bytes, write);
        let unlock = self.cpu_access(false);
        result.and(unlock)
    }
    fn cpu_access(&self, _begin: bool) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(95))
    }
}
/// Transfer only the CPU-visible portion of a plane at gralloc lock/unlock.
/// GPU consumers retain the original device resource throughout.
pub fn plane_bytes(
    image: &(impl Image + ?Sized),
    offset: u64,
    bytes: &mut [u8],
    write: bool,
) -> io::Result<()> {
    use trames_memory::PAGE_SIZE;
    if !offset.is_multiple_of(PAGE_SIZE)
        || offset
            .checked_add(bytes.len() as u64)
            .is_none_or(|end| end > image.info().size)
    {
        return Err(io::Error::from_raw_os_error(22));
    }
    for (i, chunk) in bytes.chunks_mut(PAGE_SIZE as usize).enumerate() {
        let page = image.cpu_source(offset + i as u64 * PAGE_SIZE, PAGE_SIZE)?;
        if write {
            page.write(0, chunk)
        } else {
            page.read(0, chunk)
        }
        .map_err(|_| io::Error::from_raw_os_error(5))?;
    }
    Ok(())
}
/// A native bridge marker contains ownership only, never pixel copies or a
/// guest-supplied pointer. Its original SharedFile export proves provenance.
pub struct ImageAttachment(pub Arc<dyn Image>);
/// Real per-caller files_struct authority, supplied only for native FD operations.
pub trait ImageFds: Send + Sync {
    fn lookup(&self, fd: u32) -> io::Result<Arc<dyn Image>>;
    fn insert(&self, image: Arc<dyn Image>) -> io::Result<u32>;
    fn close(&self, fd: u32);
}
#[cfg(target_os = "android")]
mod android;
#[cfg(any(
    target_vendor = "apple",
    windows,
    target_os = "android",
    target_os = "linux",
    target_os = "none"
))]
mod cpu;
#[cfg(target_os = "android")]
pub use android::{AndroidBuffer, Context};
#[cfg(any(windows, target_os = "linux", target_os = "none"))]
mod linear;
#[cfg(target_os = "none")]
pub use linear::Context;
#[cfg(not(any(target_os = "none", target_os = "android")))]
mod native;
#[cfg(not(any(target_os = "none", target_os = "android")))]
pub use native::Context;
#[cfg(target_vendor = "apple")]
pub mod completion;
