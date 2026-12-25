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
    fn cpu_access(&self, _begin: bool) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(95))
    }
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
#[cfg(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "none"
))]
mod cpu;
#[cfg(any(windows, target_os = "linux", target_os = "none"))]
mod linear;
#[cfg(target_os = "none")]
pub use linear::Context;
#[cfg(not(target_os = "none"))]
mod native;
#[cfg(not(target_os = "none"))]
pub use native::Context;
#[cfg(target_vendor = "apple")]
pub mod completion;
