// SPDX-License-Identifier: GPL-3.0-or-later
//! Materialize an immutable decoder output only on explicit CPU access.
//! The two exported FDs share one frame lease and one canonical snapshot.
use alloc::{sync::Arc, vec::Vec};
use trames_graphics::{Format, Image, ImageInfo};
use trames_memory::{PageBacking, PAGE_SIZE};
use trames_shared::{io, Published};

pub type Planes = [Arc<dyn Image>; 2];
type Download = dyn Fn(usize) -> Result<Vec<u8>, i64> + Send + Sync;
struct Frame {
    #[cfg(target_os = "none")]
    token: u64,
    #[cfg(windows)]
    native: Arc<super::native::Frame>,
    read: Arc<Download>,
    planes: Published<Planes>,
}
pub fn lazy_nv12(
    w: u32,
    h: u32,
    #[cfg(target_os = "none")] token: u64,
    #[cfg(windows)] native: Arc<super::native::Frame>,
    read: Arc<Download>,
) -> Result<Planes, i64> {
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return Err(-5);
    }
    let frame = Arc::new(Frame {
        #[cfg(target_os = "none")]
        token,
        #[cfg(windows)]
        native,
        read,
        planes: Published::new(),
    });
    let make = |format, width, height, index| {
        let pitch = u64::from(w).next_multiple_of(64);
        Arc::new(Plane {
            frame: frame.clone(),
            index,
            info: ImageInfo {
                format,
                width,
                height,
                pitch,
                size: pitch * u64::from(height),
            },
        }) as Arc<dyn Image>
    };
    Ok([
        make(Format::R8, w, h, 0),
        make(Format::Rg8, w / 2, h / 2, 1),
    ])
}
struct Plane {
    frame: Arc<Frame>,
    index: usize,
    info: ImageInfo,
}
fn error() -> io::Error {
    io::Error::from_raw_os_error(5)
}
impl Plane {
    fn download(&self) -> io::Result<[Arc<dyn Image>; 2]> {
        let w = self.info.width << self.index;
        let h = self.info.height << self.index;
        let len = (w as usize * h as usize).checked_mul(3).ok_or_else(error)? / 2;
        let raw = (self.frame.read)(len).map_err(|_| error())?;
        if raw.len() != len {
            return Err(error());
        }
        let ctx = trames_graphics::Context::default();
        let planes = [
            ctx.allocate(Format::R8, w, h)?,
            ctx.allocate(Format::Rg8, w / 2, h / 2)?,
        ];
        let mut rows = raw.chunks_exact(w as usize);
        for image in &planes {
            let info = image.info();
            let pages = image.cpu_pages(0, info.size.next_multiple_of(PAGE_SIZE))?;
            for y in 0..info.height {
                let mut pos = u64::from(y) * info.pitch;
                let mut src = rows.next().ok_or_else(error)?;
                while !src.is_empty() {
                    let offset = (pos % PAGE_SIZE) as usize;
                    let n = src.len().min(PAGE_SIZE as usize - offset);
                    pages[(pos / PAGE_SIZE) as usize]
                        .write(offset, &src[..n])
                        .map_err(|_| error())?;
                    pos += n as u64;
                    src = &src[n..];
                }
            }
        }
        Ok(planes)
    }
}
// SAFETY: each plane pins the original immutable frame. CPU aliases share
// one published linear snapshot with the pitch and size advertised above.
unsafe impl Image for Plane {
    fn info(&self) -> ImageInfo {
        self.info
    }
    #[cfg(target_os = "none")]
    fn video_plane(&self) -> Option<(u64, u32)> {
        Some((self.frame.token, self.index as u32))
    }
    #[cfg(windows)]
    unsafe fn native_texture(
        &self,
        device: trames_graphics::NativeDevice,
    ) -> io::Result<Arc<trames_graphics::Texture>> {
        self.frame.native.texture(device, self.index as u32)
    }
    fn cpu_source(&self, offset: u64, length: u64) -> io::Result<Arc<dyn PageBacking>> {
        let planes = &self.frame.planes;
        if planes.get().is_none() {
            let _ = planes.set(self.download()?);
        }
        planes.get().ok_or_else(error)?[self.index].cpu_source(offset, length)
    }
    fn cpu_access(&self, _: bool) -> io::Result<()> {
        Ok(())
    }
}
